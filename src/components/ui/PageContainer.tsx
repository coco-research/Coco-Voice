import React from "react";

export interface PageContainerProps extends React.HTMLAttributes<HTMLElement> {
  as?: "div" | "section";
  "data-testid"?: string;
  "data-route-domain"?: string;
}

export const PageContainer: React.FC<PageContainerProps> = ({
  as: Tag = "div",
  className = "",
  children,
  ...rest
}) => (
  <Tag
    data-ui="page-container"
    className={className ? `w-full min-w-0 ${className}` : "w-full min-w-0"}
    {...rest}
  >
    {children}
  </Tag>
);
